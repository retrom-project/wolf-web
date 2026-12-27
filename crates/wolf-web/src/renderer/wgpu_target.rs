//! Browser WebGPU / WebGL2 `wgpu` canvas render target (`wasm32` only) with
//! device-lost & uncaptured-error telemetry, non-blocking async recovery backoff,
//! and cross-backend fallback (`WebGPU -> WebGL2 -> Software2D`).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use wasm_bindgen::JsCast;
use wolf_core::host::Diagnostic;
use wolf_core::render_scene::{DynamicRgbaImage, RenderScene, TextureRef};
use wolf_render::wgpu_backend::{
    BakedFilterCacheStats, DEFAULT_MAX_TEXTURE_CACHE_BYTES, GpuDeviceHealth, TextureAtlasStats,
    TextureCacheStats, WgpuCompositor,
};

use super::recovery::{
    RecoveryViewportState, SurfaceFailureTracker, build_recovery_plan, diag_backend_fallback,
    diag_device_lost, diag_device_recovered, diag_uncaptured_error,
    recommended_texture_cache_bytes,
};
use super::{RenderBackendKind, SoftwareTarget};
use crate::error::WebHostError;

struct ActiveGpuState {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    compositor: WgpuCompositor,
    health: Arc<GpuDeviceHealth>,
}

enum RecoveryOutcome {
    RebuiltGpu {
        state: Box<ActiveGpuState>,
        backend: RenderBackendKind,
        attempt: u32,
    },
    FallbackSoftware {
        target: SoftwareTarget,
        from: RenderBackendKind,
        reason: String,
    },
}

pub(super) enum WgpuPollOutcome {
    Healthy,
    Recovering,
    Rebuilt,
    FallbackSoftware(SoftwareTarget),
}

pub struct WgpuCanvasTarget {
    pub(super) kind: RenderBackendKind,
    canvas: web_sys::OffscreenCanvas,
    latest_viewport: Rc<Cell<[u32; 2]>>,
    max_texture_cache_bytes: Option<usize>,
    active: Option<ActiveGpuState>,
    recovery_slot: Rc<RefCell<Option<RecoveryOutcome>>>,
    recovering: bool,
    failed_backend: RenderBackendKind,
    failure_reason: String,
    surface_failures: SurfaceFailureTracker,
    pending_diagnostics: Vec<Diagnostic>,
    captured_ids: BTreeSet<u64>,
    captured_map_ids: BTreeSet<u64>,
    live_dynamic_text: BTreeSet<(i32, u64)>,
    last_font_weight: u8,
    has_rendered_frame: bool,
}

fn probe_device_memory_gib() -> Option<f64> {
    let global = js_sys::global();
    let nav = js_sys::Reflect::get(&global, &wasm_bindgen::JsValue::from_str("navigator")).ok()?;
    let mem = js_sys::Reflect::get(&nav, &wasm_bindgen::JsValue::from_str("deviceMemory")).ok()?;
    mem.as_f64().filter(|v| v.is_finite() && *v > 0.0)
}

async fn sleep_ms(delay_ms: u32) {
    if delay_ms == 0 {
        return;
    }
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let global = js_sys::global();
        if let Ok(set_timeout) =
            js_sys::Reflect::get(&global, &wasm_bindgen::JsValue::from_str("setTimeout"))
            && let Some(func) = set_timeout.dyn_ref::<js_sys::Function>()
        {
            let _ = func.call2(
                &global,
                &resolve,
                &wasm_bindgen::JsValue::from_f64(f64::from(delay_ms)),
            );
            return;
        }
        let _ = resolve.call0(&wasm_bindgen::JsValue::UNDEFINED);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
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
    let mut probe_compositor = WgpuCompositor::new(&probe_device, &probe_queue, probe_fmt, [1, 1]);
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

impl ActiveGpuState {
    async fn try_init(
        canvas: web_sys::OffscreenCanvas,
        kind: RenderBackendKind,
        viewport: [u32; 2],
        max_texture_cache_bytes: Option<usize>,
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

        let health = GpuDeviceHealth::new();
        health.attach_to_device(&device);

        let caps = surface.get_capabilities(&adapter);
        let format = select_surface_format(&caps, "surface reported zero supported formats")?;
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Opaque);
        let config = make_surface_config(format, alpha_mode, width, height);
        surface.configure(&device, &config);

        let mut compositor = WgpuCompositor::new(&device, &queue, format, [width, height]);
        let budget = max_texture_cache_bytes.unwrap_or_else(|| {
            recommended_texture_cache_bytes(
                kind,
                adapter.limits().max_texture_dimension_2d,
                probe_device_memory_gib(),
            )
        });
        compositor.set_max_texture_cache_bytes(budget);

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            surface,
            config,
            compositor,
            health,
        })
    }
}

fn fallback_to_software_outcome(
    canvas: web_sys::OffscreenCanvas,
    viewport: [u32; 2],
    from: RenderBackendKind,
    last_err: String,
) -> RecoveryOutcome {
    let (target, reason) = match SoftwareTarget::with_offscreen_canvas(canvas, viewport) {
        Ok(target) => (target, last_err),
        Err(err) => (
            SoftwareTarget::new(),
            format!(
                "{last_err}; OffscreenCanvas 2D context locked/unavailable ({err}), falling back to headless software2d until host replaces canvas"
            ),
        ),
    };
    RecoveryOutcome::FallbackSoftware {
        target,
        from,
        reason,
    }
}

async fn run_async_gpu_recovery(
    canvas: web_sys::OffscreenCanvas,
    failed_backend: RenderBackendKind,
    latest_viewport: Rc<Cell<[u32; 2]>>,
    max_texture_cache_bytes: Option<usize>,
    initial_reason: String,
) -> RecoveryOutcome {
    let steps = build_recovery_plan(failed_backend);
    let mut last_err = initial_reason;
    for step in steps {
        sleep_ms(step.backoff_ms).await;
        let current_viewport = latest_viewport.get();
        match step.backend {
            RenderBackendKind::WebGpu | RenderBackendKind::WebGl2 => {
                match ActiveGpuState::try_init(
                    canvas.clone(),
                    step.backend,
                    current_viewport,
                    max_texture_cache_bytes,
                )
                .await
                {
                    Ok(state) => {
                        return RecoveryOutcome::RebuiltGpu {
                            state: Box::new(state),
                            backend: step.backend,
                            attempt: step.attempt,
                        };
                    }
                    Err(err) => {
                        last_err =
                            format!("{} attempt {}: {err}", step.backend.as_str(), step.attempt);
                    }
                }
            }
            RenderBackendKind::Software2d => {
                return fallback_to_software_outcome(
                    canvas,
                    current_viewport,
                    failed_backend,
                    last_err,
                );
            }
        }
    }
    fallback_to_software_outcome(canvas, latest_viewport.get(), failed_backend, last_err)
}

impl WgpuCanvasTarget {
    pub(super) async fn try_init(
        canvas: web_sys::OffscreenCanvas,
        kind: RenderBackendKind,
        viewport: [u32; 2],
    ) -> Result<Self, WebHostError> {
        let vp = RecoveryViewportState::new(viewport).latest_viewport();
        let state = ActiveGpuState::try_init(canvas.clone(), kind, vp, None).await?;
        Ok(Self {
            kind,
            canvas,
            latest_viewport: Rc::new(Cell::new(vp)),
            max_texture_cache_bytes: None,
            active: Some(state),
            recovery_slot: Rc::new(RefCell::new(None)),
            recovering: false,
            failed_backend: kind,
            failure_reason: String::new(),
            surface_failures: SurfaceFailureTracker::default(),
            pending_diagnostics: Vec::new(),
            captured_ids: BTreeSet::new(),
            captured_map_ids: BTreeSet::new(),
            live_dynamic_text: BTreeSet::new(),
            last_font_weight: 5,
            has_rendered_frame: false,
        })
    }

    pub(super) const fn is_recovering(&self) -> bool {
        self.recovering
    }

    pub(super) fn set_max_texture_cache_bytes(&mut self, bytes: usize) {
        let clamped = bytes.max(1);
        self.max_texture_cache_bytes = Some(clamped);
        if let Some(active) = self.active.as_mut() {
            active.compositor.set_max_texture_cache_bytes(clamped);
        }
    }

    pub(super) fn texture_cache_stats(&self) -> TextureCacheStats {
        if let Some(active) = self.active.as_ref() {
            active.compositor.texture_cache_stats()
        } else {
            TextureCacheStats {
                resident_entries: 0,
                resident_bytes: 0,
                max_bytes: self
                    .max_texture_cache_bytes
                    .unwrap_or(DEFAULT_MAX_TEXTURE_CACHE_BYTES),
                hits: 0,
                evictions: 0,
            }
        }
    }

    pub(super) fn atlas_stats(&self) -> TextureAtlasStats {
        self.active
            .as_ref()
            .map_or_else(TextureAtlasStats::default, |active| {
                active.compositor.atlas_stats()
            })
    }

    pub(super) fn baked_filter_telemetry(&self) -> (usize, BakedFilterCacheStats) {
        self.active
            .as_ref()
            .map_or((0, BakedFilterCacheStats::default()), |active| {
                (
                    active.compositor.baked_filter_bytes(),
                    active.compositor.baked_filter_stats(),
                )
            })
    }

    pub(super) fn pin_scene_textures(&mut self, scene: &RenderScene) {
        if let Some(active) = self.active.as_mut() {
            active.compositor.pin_scene_textures(scene);
        }
    }

    #[cfg(test)]
    pub(super) fn simulate_device_lost(&mut self, reason: &str) {
        if let Some(active) = self.active.as_ref() {
            active.health.simulate_device_lost(reason);
        }
    }

    fn begin_async_recovery(&mut self, reason: String) {
        if self.recovering {
            return;
        }
        if let Some(old) = self.active.take() {
            old.health.mark_intentional_destroy();
            old.device.destroy();
            drop(old);
        }
        self.captured_ids.clear();
        self.captured_map_ids.clear();
        self.live_dynamic_text.clear();
        self.has_rendered_frame = false;
        self.recovering = true;
        self.failed_backend = self.kind;
        self.failure_reason.clone_from(&reason);
        self.pending_diagnostics
            .push(diag_device_lost(self.kind, &reason));

        let slot = Rc::clone(&self.recovery_slot);
        let canvas = self.canvas.clone();
        let failed_backend = self.kind;
        let latest_viewport = Rc::clone(&self.latest_viewport);
        let budget = self.max_texture_cache_bytes;
        wasm_bindgen_futures::spawn_local(async move {
            let outcome =
                run_async_gpu_recovery(canvas, failed_backend, latest_viewport, budget, reason)
                    .await;
            *slot.borrow_mut() = Some(outcome);
        });
    }

    pub(super) fn poll_recovery(
        &mut self,
        diagnostics_out: &mut Vec<Diagnostic>,
    ) -> WgpuPollOutcome {
        if let Some(active) = self.active.as_ref()
            && let Some(err) = active.health.take_uncaptured_error()
        {
            self.pending_diagnostics
                .push(diag_uncaptured_error(self.kind, &err));
        }

        if self.recovering {
            let maybe_done = self.recovery_slot.borrow_mut().take();
            match maybe_done {
                None => {
                    diagnostics_out.append(&mut self.pending_diagnostics);
                    return WgpuPollOutcome::Recovering;
                }
                Some(RecoveryOutcome::RebuiltGpu {
                    mut state,
                    backend,
                    attempt,
                }) => {
                    if let Some(budget) = self.max_texture_cache_bytes {
                        state.compositor.set_max_texture_cache_bytes(budget);
                    }
                    // Immediately synchronize surface & compositor to any viewport resize that
                    // arrived while async recovery (or `ActiveGpuState::try_init`) was in flight.
                    let rebuilt_viewport = [state.config.width, state.config.height];
                    let vp_tracker = RecoveryViewportState::new(self.latest_viewport.get());
                    if let Some([w, h]) = vp_tracker.pending_reconfigure(rebuilt_viewport) {
                        self.canvas.set_width(w);
                        self.canvas.set_height(h);
                        state.config.width = w;
                        state.config.height = h;
                        state.surface.configure(&state.device, &state.config);
                        state.compositor.resize(&state.device, &state.queue, [w, h]);
                    }
                    self.active = Some(*state);
                    self.kind = backend;
                    self.recovering = false;
                    self.surface_failures.record_success();
                    self.captured_ids.clear();
                    self.captured_map_ids.clear();
                    self.live_dynamic_text.clear();
                    self.has_rendered_frame = false;
                    if backend == self.failed_backend {
                        self.pending_diagnostics
                            .push(diag_device_recovered(backend, attempt));
                    } else {
                        self.pending_diagnostics.push(diag_backend_fallback(
                            self.failed_backend,
                            backend,
                            &self.failure_reason,
                        ));
                    }
                    diagnostics_out.append(&mut self.pending_diagnostics);
                    return WgpuPollOutcome::Rebuilt;
                }
                Some(RecoveryOutcome::FallbackSoftware {
                    mut target,
                    from,
                    reason,
                }) => {
                    target.resize(self.latest_viewport.get());
                    self.recovering = false;
                    self.pending_diagnostics.push(diag_backend_fallback(
                        from,
                        RenderBackendKind::Software2d,
                        &reason,
                    ));
                    diagnostics_out.append(&mut self.pending_diagnostics);
                    return WgpuPollOutcome::FallbackSoftware(target);
                }
            }
        }

        if let Some(active) = self.active.as_ref()
            && active.health.is_device_lost()
        {
            let reason = active
                .health
                .last_error()
                .unwrap_or_else(|| "wgpu device lost callback triggered".to_owned());
            self.begin_async_recovery(reason);
            diagnostics_out.append(&mut self.pending_diagnostics);
            return WgpuPollOutcome::Recovering;
        }

        diagnostics_out.append(&mut self.pending_diagnostics);
        WgpuPollOutcome::Healthy
    }

    pub(super) fn upload_rgba_texture(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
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
        active.compositor.upload_rgba_texture(
            &active.device,
            &active.queue,
            key,
            width,
            height,
            rgba,
        );
    }

    pub(super) fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        active
            .compositor
            .sync_dynamic_images(&active.device, &active.queue, dynamic_images)?;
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
        let Some(active) = self.active.as_ref() else {
            return false;
        };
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
        active.compositor.texture_dimensions(key).is_some()
    }

    pub(super) fn needs_offscreen_for_capture(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| self.has_rendered_frame && !a.compositor.offscreen_holds_last_scene())
    }

    pub(super) fn materialize_offscreen_scene(
        &mut self,
        scene: &RenderScene,
    ) -> Result<(), WebHostError> {
        self.ensure_viewport(scene.backing_dimensions());
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let mut encoder = active
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wolf-web offscreen materialize encoder"),
            });
        active.compositor.encode_scene_offscreen_only(
            &active.device,
            &active.queue,
            &mut encoder,
            scene,
        )?;
        active.queue.submit(std::iter::once(encoder.finish()));
        self.has_rendered_frame = true;
        Ok(())
    }

    pub(super) fn capture_screen(&mut self, capture_id: u64) {
        if self.active.is_none() || !self.captured_ids.insert(capture_id) {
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
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let mut encoder = active
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wolf-web screen capture encoder"),
            });
        active
            .compositor
            .capture_current_offscreen(&active.device, &mut encoder, capture_id);
        active.queue.submit(std::iter::once(encoder.finish()));
    }

    pub(super) fn capture_map_scene(
        &mut self,
        capture_id: u64,
        map_scene: &RenderScene,
    ) -> Result<(), WebHostError> {
        if self.active.is_none() || !self.captured_map_ids.insert(capture_id) {
            return Ok(());
        }
        self.ensure_viewport(map_scene.backing_dimensions());
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let mut encoder = active
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wolf-web map capture encoder"),
            });
        active.compositor.encode_scene_offscreen_only(
            &active.device,
            &active.queue,
            &mut encoder,
            map_scene,
        )?;
        active
            .compositor
            .capture_current_offscreen_map(&active.device, &mut encoder, capture_id);
        active.queue.submit(std::iter::once(encoder.finish()));
        Ok(())
    }

    pub(super) fn reset_captures(&mut self) {
        self.captured_ids.clear();
        self.captured_map_ids.clear();
        self.live_dynamic_text.clear();
        if let Some(active) = self.active.as_mut() {
            active.compositor.clear_capture_textures();
            active.compositor.clear_video_textures();
            active.compositor.clear_dynamic_rgba_textures();
        }
        self.has_rendered_frame = false;
    }

    pub(super) fn reset_for_remount(&mut self) {
        self.captured_ids.clear();
        self.captured_map_ids.clear();
        self.live_dynamic_text.clear();
        if let Some(active) = self.active.as_mut() {
            active.compositor.clear_all_textures();
        }
        self.has_rendered_frame = false;
    }

    pub(super) fn remove_video_texture(&mut self, picture_id: i32) {
        if let Some(active) = self.active.as_mut() {
            active.compositor.remove_video_texture(picture_id);
        }
    }

    pub(super) fn resize(&mut self, viewport: [u32; 2]) {
        self.ensure_viewport(viewport);
    }

    fn ensure_viewport(&mut self, viewport: [u32; 2]) {
        let [w, h] = RecoveryViewportState::new(viewport).latest_viewport();
        self.latest_viewport.set([w, h]);
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.config.width != w || active.config.height != h {
            self.canvas.set_width(w);
            self.canvas.set_height(h);
            active.config.width = w;
            active.config.height = h;
            active.surface.configure(&active.device, &active.config);
            active
                .compositor
                .resize(&active.device, &active.queue, [w, h]);
        }
    }

    pub(super) fn render_scene(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        self.ensure_viewport(scene.backing_dimensions());
        if self.recovering {
            return Ok(());
        }
        let device_lost_reason = self.active.as_ref().and_then(|active| {
            active.health.is_device_lost().then(|| {
                active
                    .health
                    .last_error()
                    .unwrap_or_else(|| "wgpu device lost".to_owned())
            })
        });
        if let Some(reason) = device_lost_reason {
            self.begin_async_recovery(reason);
            return Ok(());
        }

        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let frame = match active.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated => {
                active.surface.configure(&active.device, &active.config);
                if let Some(escalated) = self.surface_failures.record_failure("surface outdated") {
                    self.begin_async_recovery(escalated);
                }
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                let recreated = active
                    .instance
                    .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(self.canvas.clone()));
                match recreated {
                    Ok(surface) => {
                        let _ = active.adapter.get_info();
                        surface.configure(&active.device, &active.config);
                        active.surface = surface;
                        if let Some(escalated) =
                            self.surface_failures.record_failure("surface lost")
                        {
                            self.begin_async_recovery(escalated);
                        }
                    }
                    Err(err) => {
                        let reason = format!("surface recreation failed: {err}");
                        self.begin_async_recovery(reason);
                    }
                }
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                if let Some(escalated) = self
                    .surface_failures
                    .record_failure("wgpu surface validation error")
                {
                    self.begin_async_recovery(escalated);
                }
                return Ok(());
            }
        };

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = active
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wolf-web scene encoder"),
            });
        active.compositor.encode_scene(
            &active.device,
            &active.queue,
            &mut encoder,
            &view,
            scene,
        )?;
        active.queue.submit(std::iter::once(encoder.finish()));
        self.has_rendered_frame = true;
        self.surface_failures.record_success();
        active.queue.present(frame);
        Ok(())
    }
}

//! Deterministic test-only simulated GPU render target exercising `GpuDeviceHealth`,
//! device-loss drop/rebuild, cross-backend fallback, and lossless first-frame rehydration.

use std::collections::BTreeMap;
use std::sync::Arc;

use wolf_core::host::Diagnostic;
use wolf_core::render_scene::{DynamicRgbaImage, RenderScene, TextureRef};
use wolf_render::software::SoftwareSurface;
use wolf_render::wgpu_backend::{
    BakedFilterCacheStats, DEFAULT_MAX_TEXTURE_CACHE_BYTES, GpuDeviceHealth, TextureAtlasStats,
    TextureCacheStats,
};

use super::recovery::{
    GpuRecoveryStep, RecoveryViewportState, SurfaceFailureTracker, build_recovery_plan,
    diag_backend_fallback, diag_device_lost, diag_device_recovered, diag_uncaptured_error,
};
use super::{RenderBackendKind, SoftwareTarget};
use crate::error::WebHostError;

/// Scripted recovery behavior for deterministic native unit tests of device-lost handling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulatedRecoveryPolicy {
    /// Succeed rebuilding the same GPU backend on attempt `succeed_on_attempt` (`1..=3`).
    RebuildSameBackend { succeed_on_attempt: u32 },
    /// Fail all same-backend retries and fall back to `WebGl2` (if starting from `WebGpu`).
    FallbackToWebGl2,
    /// Fail all GPU rebuild attempts and fall back to `Software2d`.
    FallbackToSoftware,
}

pub enum SimulatedPollOutcome {
    Healthy,
    Recovering,
    Rebuilt,
    FallbackSoftware(Box<SoftwareTarget>),
}

/// Test-only GPU target wrapping a real [`GpuDeviceHealth`] flag and a droppable inner renderer
/// so native tests can deterministically trigger device loss, verify old handles are dropped,
/// advance recovery attempts step-by-step, and inspect the exact rendered pixels after recovery.
pub struct SimulatedGpuTarget {
    pub(super) kind: RenderBackendKind,
    health: Arc<GpuDeviceHealth>,
    inner: Option<SoftwareTarget>,
    recovering: bool,
    failed_backend: RenderBackendKind,
    failure_reason: String,
    plan: Vec<GpuRecoveryStep>,
    plan_cursor: usize,
    policy: SimulatedRecoveryPolicy,
    recorded_steps: Vec<GpuRecoveryStep>,
    surface_failures: SurfaceFailureTracker,
    pending_diagnostics: Vec<Diagnostic>,
    max_texture_cache_bytes: usize,
    rebuild_count: u32,
    viewport_state: RecoveryViewportState,
    recovery_started_viewport: [u32; 2],
    active_surface_viewport: [u32; 2],
    surface_reconfigure_count: u32,
}

impl SimulatedGpuTarget {
    pub fn new(kind: RenderBackendKind, policy: SimulatedRecoveryPolicy) -> Self {
        let initial_vp = [320, 240];
        Self {
            kind,
            health: GpuDeviceHealth::new(),
            inner: Some(SoftwareTarget::new()),
            recovering: false,
            failed_backend: kind,
            failure_reason: String::new(),
            plan: Vec::new(),
            plan_cursor: 0,
            policy,
            recorded_steps: Vec::new(),
            surface_failures: SurfaceFailureTracker::default(),
            pending_diagnostics: Vec::new(),
            max_texture_cache_bytes: DEFAULT_MAX_TEXTURE_CACHE_BYTES,
            rebuild_count: 0,
            viewport_state: RecoveryViewportState::new(initial_vp),
            recovery_started_viewport: initial_vp,
            active_surface_viewport: initial_vp,
            surface_reconfigure_count: 0,
        }
    }

    pub fn resize(&mut self, viewport: [u32; 2]) {
        let clamped = self.viewport_state.record_resize(viewport);
        if self.inner.is_some() && self.active_surface_viewport != clamped {
            self.active_surface_viewport = clamped;
            self.surface_reconfigure_count = self.surface_reconfigure_count.saturating_add(1);
        }
    }

    pub fn active_surface_viewport(&self) -> [u32; 2] {
        self.active_surface_viewport
    }

    pub fn latest_viewport(&self) -> [u32; 2] {
        self.viewport_state.latest_viewport()
    }

    pub fn surface_reconfigure_count(&self) -> u32 {
        self.surface_reconfigure_count
    }

    pub fn health(&self) -> &Arc<GpuDeviceHealth> {
        &self.health
    }

    pub fn is_recovering(&self) -> bool {
        self.recovering
    }

    pub fn has_active_compositor(&self) -> bool {
        self.inner.is_some()
    }

    pub fn rebuild_count(&self) -> u32 {
        self.rebuild_count
    }

    pub fn recorded_steps(&self) -> &[GpuRecoveryStep] {
        &self.recorded_steps
    }

    pub fn simulate_device_lost(&mut self, reason: &str) {
        self.health.simulate_device_lost(reason);
    }

    pub fn simulate_surface_failure(&mut self, reason: &str) {
        if let Some(escalated) = self.surface_failures.record_failure(reason) {
            self.health.simulate_device_lost(&escalated);
        }
    }

    pub fn last_surface(&self) -> Option<&SoftwareSurface> {
        self.inner.as_ref().and_then(SoftwareTarget::last_surface)
    }

    pub fn last_surface_arc(&self) -> Option<Arc<SoftwareSurface>> {
        self.inner
            .as_ref()
            .and_then(SoftwareTarget::last_surface_arc)
    }

    pub fn set_max_texture_cache_bytes(&mut self, bytes: usize) {
        self.max_texture_cache_bytes = bytes.max(1);
    }

    pub fn texture_cache_stats(&self) -> TextureCacheStats {
        TextureCacheStats {
            resident_entries: 0,
            resident_bytes: 0,
            max_bytes: self.max_texture_cache_bytes,
            hits: 0,
            evictions: 0,
        }
    }

    pub fn atlas_stats(&self) -> TextureAtlasStats {
        TextureAtlasStats::default()
    }

    pub fn baked_filter_telemetry(&self) -> (usize, BakedFilterCacheStats) {
        (0, BakedFilterCacheStats::default())
    }

    pub fn upload_rgba_texture(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError> {
        if let Some(inner) = self.inner.as_mut() {
            inner.upload_rgba_texture(key, width, height, rgba)?;
        }
        Ok(())
    }

    pub fn has_texture(&self, key: &TextureRef) -> bool {
        self.inner.as_ref().is_some_and(|i| i.has_texture(key))
    }

    pub fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        if let Some(inner) = self.inner.as_mut() {
            inner.sync_dynamic_images(dynamic_images)?;
        }
        Ok(())
    }

    pub fn sync_font_weight(&mut self, font_weight: u8) {
        if let Some(inner) = self.inner.as_mut() {
            inner.sync_font_weight(font_weight);
        }
    }

    pub fn invalidate_dynamic_text(&mut self) {
        if let Some(inner) = self.inner.as_mut() {
            inner.invalidate_dynamic_text();
        }
    }

    pub fn remove_video_texture(&mut self, picture_id: i32) {
        if let Some(inner) = self.inner.as_mut() {
            inner.remove_video_texture(picture_id);
        }
    }

    pub fn materialize_offscreen_scene(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        self.render_scene(scene)
    }

    pub fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError> {
        if let Some(inner) = self.inner.as_mut() {
            inner.capture_screen(capture_id)?;
        }
        Ok(())
    }

    pub fn capture_map_scene(
        &mut self,
        capture_id: u64,
        map_scene: &RenderScene,
    ) -> Result<(), WebHostError> {
        if let Some(inner) = self.inner.as_mut() {
            inner.capture_map_scene(capture_id, map_scene)?;
        }
        Ok(())
    }

    pub fn reset_captures(&mut self) {
        if let Some(inner) = self.inner.as_mut() {
            inner.reset_captures();
        }
    }

    pub fn reset_for_remount(&mut self) {
        if let Some(inner) = self.inner.as_mut() {
            inner.reset_for_remount();
        }
    }

    pub fn render_scene(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        self.resize(scene.backing_dimensions());
        if self.recovering || self.health.is_device_lost() {
            return Ok(());
        }
        if let Some(inner) = self.inner.as_mut() {
            inner.render_scene(scene)?;
            self.surface_failures.record_success();
        }
        Ok(())
    }

    pub fn poll_recovery(&mut self, diagnostics_out: &mut Vec<Diagnostic>) -> SimulatedPollOutcome {
        if let Some(err) = self.health.take_uncaptured_error() {
            self.pending_diagnostics
                .push(diag_uncaptured_error(self.kind, &err));
        }

        if !self.recovering && self.health.is_device_lost() {
            let reason = self
                .health
                .last_error()
                .unwrap_or_else(|| "simulated GPU device lost".to_owned());
            self.health.mark_intentional_destroy();
            // Drop the old compositor/state cleanly so zero stale handles survive.
            self.inner = None;
            self.recovering = true;
            self.recovery_started_viewport = self.viewport_state.latest_viewport();
            self.failed_backend = self.kind;
            self.failure_reason.clone_from(&reason);
            self.plan = build_recovery_plan(self.kind);
            self.plan_cursor = 0;
            self.pending_diagnostics
                .push(diag_device_lost(self.kind, &reason));
            diagnostics_out.append(&mut self.pending_diagnostics);
            return SimulatedPollOutcome::Recovering;
        }

        if !self.recovering {
            diagnostics_out.append(&mut self.pending_diagnostics);
            return SimulatedPollOutcome::Healthy;
        }

        let Some(&step) = self.plan.get(self.plan_cursor) else {
            self.recovering = false;
            self.pending_diagnostics.push(diag_backend_fallback(
                self.failed_backend,
                RenderBackendKind::Software2d,
                &self.failure_reason,
            ));
            diagnostics_out.append(&mut self.pending_diagnostics);
            return SimulatedPollOutcome::FallbackSoftware(Box::default());
        };
        self.plan_cursor += 1;
        self.recorded_steps.push(step);

        let succeeded = match (&self.policy, step.backend) {
            (SimulatedRecoveryPolicy::RebuildSameBackend { succeed_on_attempt }, backend)
                if backend == self.failed_backend =>
            {
                step.attempt >= *succeed_on_attempt
            }
            (SimulatedRecoveryPolicy::FallbackToWebGl2, RenderBackendKind::WebGl2)
            | (_, RenderBackendKind::Software2d) => true,
            _ => false,
        };

        if !succeeded {
            diagnostics_out.append(&mut self.pending_diagnostics);
            return SimulatedPollOutcome::Recovering;
        }

        self.recovering = false;
        if step.backend == RenderBackendKind::Software2d {
            self.pending_diagnostics.push(diag_backend_fallback(
                self.failed_backend,
                RenderBackendKind::Software2d,
                &self.failure_reason,
            ));
            diagnostics_out.append(&mut self.pending_diagnostics);
            return SimulatedPollOutcome::FallbackSoftware(Box::default());
        }

        // Rebuild a clean fresh compositor & health handle. Simulate the async rebuild landing
        // with the stale `recovery_started_viewport`, then immediately reconfiguring to
        // `viewport_state.latest_viewport()` just like `WgpuCanvasTarget::poll_recovery`.
        self.health = GpuDeviceHealth::new();
        self.inner = Some(SoftwareTarget::new());
        self.kind = step.backend;
        self.rebuild_count = self.rebuild_count.saturating_add(1);
        let rebuilt_viewport = self.recovery_started_viewport;
        self.active_surface_viewport = rebuilt_viewport;
        if let Some(latest) = self.viewport_state.pending_reconfigure(rebuilt_viewport) {
            self.active_surface_viewport = latest;
            self.surface_reconfigure_count = self.surface_reconfigure_count.saturating_add(1);
        }
        if step.backend == self.failed_backend {
            self.pending_diagnostics
                .push(diag_device_recovered(step.backend, step.attempt));
        } else {
            self.pending_diagnostics.push(diag_backend_fallback(
                self.failed_backend,
                step.backend,
                &self.failure_reason,
            ));
        }
        diagnostics_out.append(&mut self.pending_diagnostics);
        SimulatedPollOutcome::Rebuilt
    }
}

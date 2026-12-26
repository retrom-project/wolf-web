//! Cross-platform WebGPU / WebGL2 device-lost recovery policy, backoff schedule,
//! cross-backend fallback progression, and structured diagnostic helpers.

use wolf_core::host::{Diagnostic, DiagnosticSeverity};
use wolf_render::wgpu_backend::{
    CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES, DEFAULT_MAX_TEXTURE_CACHE_BYTES, truncate_gpu_error,
};

use super::RenderBackendKind;

/// Async device-lost recovery backoff delays in milliseconds (`250ms -> 500ms -> 1000ms`).
pub const GPU_RECOVERY_BACKOFF_MS: [u32; 3] = [250, 500, 1000];
/// Maximum same-backend async rebuild attempts before falling back to the next backend.
pub const MAX_GPU_RECOVERY_ATTEMPTS: u32 = 3;
/// Consecutive surface acquisition / reconfigure failures before escalating to full device recovery.
pub const MAX_CONSECUTIVE_SURFACE_FAILURES: u32 = 3;

/// Diagnostic code emitted when a WebGPU / WebGL2 device is lost (or surface recovery escalates).
pub const DIAG_GPU_DEVICE_LOST: &str = "WOLF_GPU_DEVICE_LOST";
/// Diagnostic code emitted when the same GPU backend is cleanly rebuilt after device loss.
pub const DIAG_GPU_DEVICE_RECOVERED: &str = "WOLF_GPU_DEVICE_RECOVERED";
/// Diagnostic code emitted when recovery falls back across backends (`WebGPU -> WebGL2 -> Software2D`).
pub const DIAG_GPU_BACKEND_FALLBACK: &str = "WOLF_GPU_BACKEND_FALLBACK";
/// Diagnostic code emitted when an uncaptured `wgpu` validation/OOM/internal error occurs.
pub const DIAG_GPU_UNCAPTURED_ERROR: &str = "WOLF_GPU_UNCAPTURED_ERROR";

/// Single planned recovery step in [`build_recovery_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuRecoveryStep {
    pub backend: RenderBackendKind,
    pub attempt: u32,
    pub backoff_ms: u32,
}

/// High-level recovery phase reported by GPU targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuRecoveryPhase {
    Healthy,
    Recovering {
        failed_backend: RenderBackendKind,
        reason: String,
    },
    FallenBack {
        from: RenderBackendKind,
        to: RenderBackendKind,
        reason: String,
    },
}

/// Next backend in the cross-backend fallback chain (`WebGPU -> WebGL2 -> Software2D`).
#[inline]
pub const fn next_fallback_backend(current: RenderBackendKind) -> Option<RenderBackendKind> {
    match current {
        RenderBackendKind::WebGpu => Some(RenderBackendKind::WebGl2),
        RenderBackendKind::WebGl2 => Some(RenderBackendKind::Software2d),
        RenderBackendKind::Software2d => None,
    }
}

/// Selects a conservative (`128 MiB`) or standard (`256 MiB`) GPU texture VRAM budget based on
/// backend capability and optional host `navigator.deviceMemory` (GiB).
pub fn recommended_texture_cache_bytes(
    kind: RenderBackendKind,
    max_texture_dim: u32,
    device_memory_gib: Option<f64>,
) -> usize {
    let constrained_memory = device_memory_gib.is_some_and(|gib| gib.is_finite() && gib <= 4.0);
    if kind == RenderBackendKind::WebGl2 || max_texture_dim <= 4096 || constrained_memory {
        CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES
    } else {
        DEFAULT_MAX_TEXTURE_CACHE_BYTES
    }
}

/// Builds the bounded async recovery sequence for `failed_backend`:
/// 1. Up to 3 retries on `failed_backend` with backoff `250ms -> 500ms -> 1000ms`.
/// 2. Cross-backend fallback along `WebGPU -> WebGL2 -> Software2D`.
pub fn build_recovery_plan(failed_backend: RenderBackendKind) -> Vec<GpuRecoveryStep> {
    if failed_backend == RenderBackendKind::Software2d {
        return Vec::new();
    }
    let mut steps = Vec::with_capacity(GPU_RECOVERY_BACKOFF_MS.len() + 2);
    for (idx, &backoff_ms) in GPU_RECOVERY_BACKOFF_MS.iter().enumerate() {
        steps.push(GpuRecoveryStep {
            backend: failed_backend,
            attempt: (idx + 1) as u32,
            backoff_ms,
        });
    }
    let mut cursor = failed_backend;
    while let Some(next) = next_fallback_backend(cursor) {
        steps.push(GpuRecoveryStep {
            backend: next,
            attempt: 1,
            backoff_ms: 0,
        });
        cursor = next;
    }
    steps
}

/// Tracks repeated surface reconfiguration / acquisition failures to trigger full device recovery.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceFailureTracker {
    consecutive_failures: u32,
}

impl SurfaceFailureTracker {
    /// Resets the consecutive failure streak after a successful frame presentation.
    #[inline]
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    /// Records a surface failure; once `MAX_CONSECUTIVE_SURFACE_FAILURES` is reached, resets the
    /// streak and returns an escalation reason for full device recovery.
    pub fn record_failure(&mut self, reason: &str) -> Option<String> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= MAX_CONSECUTIVE_SURFACE_FAILURES {
            let count = self.consecutive_failures;
            self.consecutive_failures = 0;
            Some(format!(
                "surface failed {count} consecutive times: {}",
                truncate_gpu_error(reason)
            ))
        } else {
            None
        }
    }

    /// Current consecutive failure count.
    #[inline]
    pub const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

/// Tracks live logical/backing viewport updates across async GPU device-lost recovery so a
/// newly built `Surface` and `WgpuCompositor` immediately reconfigure to any resize/rotation
/// that arrived during the `250ms -> 500ms -> 1000ms` backoff window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryViewportState {
    latest_viewport: [u32; 2],
}

impl RecoveryViewportState {
    /// Creates a new tracker initialized to `viewport` (dimensions clamped `>= 1`).
    #[inline]
    pub const fn new(viewport: [u32; 2]) -> Self {
        Self {
            latest_viewport: Self::clamp(viewport),
        }
    }

    #[inline]
    const fn clamp(viewport: [u32; 2]) -> [u32; 2] {
        let w = if viewport[0] == 0 { 1 } else { viewport[0] };
        let h = if viewport[1] == 0 { 1 } else { viewport[1] };
        [w, h]
    }

    /// Records the latest host/scene viewport dimensions and returns the clamped value.
    #[inline]
    pub fn record_resize(&mut self, viewport: [u32; 2]) -> [u32; 2] {
        let clamped = Self::clamp(viewport);
        self.latest_viewport = clamped;
        clamped
    }

    /// Returns the most recently observed viewport dimensions.
    #[inline]
    pub const fn latest_viewport(&self) -> [u32; 2] {
        self.latest_viewport
    }

    /// Returns `Some(latest_viewport)` if a rebuilt GPU surface created with `rebuilt_viewport`
    /// is stale and must be immediately reconfigured upon landing in `poll_recovery`.
    #[inline]
    pub const fn pending_reconfigure(&self, rebuilt_viewport: [u32; 2]) -> Option<[u32; 2]> {
        let rebuilt = Self::clamp(rebuilt_viewport);
        if self.latest_viewport[0] != rebuilt[0] || self.latest_viewport[1] != rebuilt[1] {
            Some(self.latest_viewport)
        } else {
            None
        }
    }
}

/// Builds a structured `WOLF_GPU_DEVICE_LOST` diagnostic.
pub fn diag_device_lost(backend: RenderBackendKind, reason: &str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticSeverity::Warning,
        DIAG_GPU_DEVICE_LOST,
        format!(
            "{} device lost ({}); starting async recovery",
            backend.as_str(),
            truncate_gpu_error(reason)
        ),
        None,
    )
}

/// Builds a structured `WOLF_GPU_DEVICE_RECOVERED` diagnostic.
pub fn diag_device_recovered(backend: RenderBackendKind, attempt: u32) -> Diagnostic {
    Diagnostic::new(
        DiagnosticSeverity::Warning,
        DIAG_GPU_DEVICE_RECOVERED,
        format!(
            "{} device rebuilt cleanly on recovery attempt {attempt}/{MAX_GPU_RECOVERY_ATTEMPTS}",
            backend.as_str()
        ),
        None,
    )
}

/// Builds a structured `WOLF_GPU_BACKEND_FALLBACK` diagnostic.
pub fn diag_backend_fallback(
    from: RenderBackendKind,
    to: RenderBackendKind,
    reason: &str,
) -> Diagnostic {
    Diagnostic::new(
        DiagnosticSeverity::Warning,
        DIAG_GPU_BACKEND_FALLBACK,
        format!(
            "GPU renderer fell back from {} to {} ({})",
            from.as_str(),
            to.as_str(),
            truncate_gpu_error(reason)
        ),
        None,
    )
}

/// Builds a structured `WOLF_GPU_UNCAPTURED_ERROR` diagnostic.
pub fn diag_uncaptured_error(backend: RenderBackendKind, detail: &str) -> Diagnostic {
    Diagnostic::new(
        DiagnosticSeverity::Warning,
        DIAG_GPU_UNCAPTURED_ERROR,
        format!(
            "{} uncaptured GPU error: {}",
            backend.as_str(),
            truncate_gpu_error(detail)
        ),
        None,
    )
}

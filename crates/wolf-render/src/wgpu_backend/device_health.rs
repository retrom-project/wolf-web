//! Shared `wgpu::Device` lost & uncaptured-error telemetry handle.
//!
//! Backed by `Arc<AtomicBool>` (`device_lost`) and bounded error strings so asynchronous
//! `wgpu` callbacks never panic WASM or native runtimes and stale callbacks from a dropped
//! old device never poison a freshly rebuilt device.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Maximum UTF-8 byte length retained for GPU error summaries.
pub const MAX_GPU_ERROR_MESSAGE_LEN: usize = 256;

/// Truncates a GPU driver error string safely on a UTF-8 character boundary.
pub fn truncate_gpu_error(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.len() <= MAX_GPU_ERROR_MESSAGE_LEN {
        return trimmed.to_owned();
    }
    let mut end = MAX_GPU_ERROR_MESSAGE_LEN;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &trimmed[..end])
}

/// Lock-free device-lost flag and bounded uncaptured-error capture attached to one `wgpu::Device`.
#[derive(Debug)]
pub struct GpuDeviceHealth {
    device_lost: AtomicBool,
    intentional_destroy: AtomicBool,
    uncaptured_error_count: AtomicU64,
    last_error: Mutex<Option<String>>,
    pending_uncaptured_error: Mutex<Option<String>>,
}

impl Default for GpuDeviceHealth {
    fn default() -> Self {
        Self {
            device_lost: AtomicBool::new(false),
            intentional_destroy: AtomicBool::new(false),
            uncaptured_error_count: AtomicU64::new(0),
            last_error: Mutex::new(None),
            pending_uncaptured_error: Mutex::new(None),
        }
    }
}

impl GpuDeviceHealth {
    /// Allocates a fresh health tracker for a single `wgpu::Device` instance.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Attaches `set_device_lost_callback` and `on_uncaptured_error` to `device` so driver
    /// resets and validation/OOM faults never panic the host runtime.
    pub fn attach_to_device(self: &Arc<Self>, device: &wgpu::Device) {
        let lost_handle = Arc::clone(self);
        device.set_device_lost_callback(move |reason, message| {
            if reason == wgpu::DeviceLostReason::Destroyed
                && lost_handle.intentional_destroy.load(Ordering::Acquire)
            {
                return;
            }
            let detail = if message.trim().is_empty() {
                format!("device lost ({reason:?})")
            } else {
                format!("device lost ({reason:?}): {}", truncate_gpu_error(&message))
            };
            lost_handle.record_device_lost(&detail);
        });

        let err_handle = Arc::clone(self);
        device.on_uncaptured_error(Arc::new(move |err| {
            let detail = truncate_gpu_error(&err.to_string());
            err_handle.record_uncaptured_error(&detail);
        }));
    }

    /// Marks the owning device as intentionally torn down so its own `Destroyed` callback
    /// does not falsely trigger recovery.
    #[inline]
    pub fn mark_intentional_destroy(&self) {
        self.intentional_destroy.store(true, Ordering::Release);
    }

    /// Returns `true` once a non-intentional device loss has been observed (or simulated).
    #[inline]
    pub fn is_device_lost(&self) -> bool {
        self.device_lost.load(Ordering::Acquire)
    }

    /// Returns the most recent bounded error summary (from device loss or uncaptured error).
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Drains the latest uncaptured error summary for host diagnostic reporting.
    pub fn take_uncaptured_error(&self) -> Option<String> {
        self.pending_uncaptured_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Total number of uncaptured `wgpu` errors observed on this device.
    #[inline]
    pub fn uncaptured_error_count(&self) -> u64 {
        self.uncaptured_error_count.load(Ordering::Acquire)
    }

    /// Records a device-loss transition with a bounded diagnostic reason.
    pub fn record_device_lost(&self, reason: &str) {
        let bounded = truncate_gpu_error(reason);
        *self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bounded);
        self.device_lost.store(true, Ordering::Release);
    }

    /// Records an uncaptured `wgpu` error without panicking.
    pub fn record_uncaptured_error(&self, message: &str) {
        let bounded = truncate_gpu_error(message);
        self.uncaptured_error_count.fetch_add(1, Ordering::AcqRel);
        *self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bounded.clone());
        *self
            .pending_uncaptured_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bounded);
    }

    /// Test & surface-escalation hook simulating an asynchronous GPU device loss.
    pub fn simulate_device_lost(&self, reason: &str) {
        self.record_device_lost(reason);
    }
}

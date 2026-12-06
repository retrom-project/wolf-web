//! GPU 2D compositor (`wgpu`) and deterministic headless software reference rasterizer
//! consuming `wolf-core` [`wolf_core::render_scene::RenderScene`] draw lists.

#![forbid(unsafe_code)]

use thiserror::Error;

pub mod filter;
pub mod software;
#[cfg(feature = "wgpu-backend")]
pub mod wgpu_backend;

/// Errors returned by `wolf-render` backends.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RenderError {
    #[error("missing texture in renderer store: {0}")]
    MissingTexture(String),
    #[error("invalid texture or viewport dimensions: {0}")]
    InvalidDimensions(String),
}
